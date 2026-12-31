use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use loom_mcp::{MemoryOAuthTokenStore, OAuthToken, OAuthTokenStore};
use loom_runtime::mcp::{FileOAuthTokenStore, McpConfig, McpManager, McpServerState};
use serde_json::{Value, json};
use tempfile::tempdir;

fn write_json(path: &std::path::Path, value: &Value) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
}

fn read_http_request(stream: &mut TcpStream) -> (String, Option<String>, Value) {
    let mut buf = Vec::new();
    let mut temp = [0u8; 4096];
    let header_end = loop {
        let read = stream.read(&mut temp).expect("read headers");
        assert!(read > 0, "client closed before headers");
        buf.extend_from_slice(&temp[..read]);
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let path = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_string();
    let authorization = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("authorization")
            .then(|| value.trim().to_string())
    });
    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        let read = stream.read(&mut temp).expect("read body");
        assert!(read > 0, "client closed before body");
        buf.extend_from_slice(&temp[..read]);
    }
    let body: Value =
        serde_json::from_slice(&buf[header_end..header_end + content_length]).unwrap();
    (path, authorization, body)
}

fn write_http_response(stream: &mut TcpStream, status: &str, body: Option<&Value>) {
    let payload = body.map(|value| value.to_string()).unwrap_or_default();
    let status_line = match status {
        "200" => "HTTP/1.1 200 OK",
        "202" => "HTTP/1.1 202 Accepted",
        _ => "HTTP/1.1 400 Bad Request",
    };
    if payload.is_empty() {
        write!(
            stream,
            "{status_line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
    } else {
        write!(
            stream,
            "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            payload.len(),
            payload
        )
        .unwrap();
    }
    stream.flush().unwrap();
}

type RecordedRequests = Arc<Mutex<Vec<(String, Option<String>)>>>;

fn spawn_mcp_http_server() -> (
    String,
    RecordedRequests,
    Arc<AtomicBool>,
    thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    let log_server = log.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_server = stop.clone();
    let handle = thread::spawn(move || {
        while !stop_server.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let (path, authorization, body) = read_http_request(&mut stream);
                    log_server.lock().unwrap().push((path, authorization));
                    let method = body["method"].as_str().unwrap_or("");
                    match method {
                        "initialize" => {
                            let id = body.get("id").cloned().unwrap_or(Value::Null);
                            write_http_response(
                                &mut stream,
                                "200",
                                Some(&json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "protocolVersion": "2025-06-18",
                                        "capabilities": {"tools": {}, "resources": {}},
                                        "serverInfo": {"name": "auth-test", "version": "1.0.0"}
                                    }
                                })),
                            );
                        }
                        "notifications/initialized" => {
                            write_http_response(&mut stream, "202", None);
                        }
                        "tools/list" => {
                            let id = body.get("id").cloned().unwrap_or(Value::Null);
                            write_http_response(
                                &mut stream,
                                "200",
                                Some(&json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {"tools": [{"name": "echo", "inputSchema": {"type": "object"}}]}
                                })),
                            );
                        }
                        "resources/list" => {
                            let id = body.get("id").cloned().unwrap_or(Value::Null);
                            write_http_response(
                                &mut stream,
                                "200",
                                Some(&json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {"resources": []}
                                })),
                            );
                        }
                        _ => write_http_response(&mut stream, "400", None),
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("accept failed: {error}"),
            }
        }
    });
    (format!("http://{addr}"), log, stop, handle)
}

#[tokio::test]
async fn injected_memory_oauth_store_sends_token_to_configured_endpoint() {
    let dir = tempdir().unwrap();
    let user_dir = dir.path().join("user");
    std::fs::create_dir_all(&user_dir).unwrap();
    let (base, log, stop, handle) = spawn_mcp_http_server();
    let url = format!("{base}/mcp");
    let user_path = user_dir.join("mcp.json");
    write_json(&user_path, &json!({"mcpServers": {"remote": {"url": url}}}));
    let store = Arc::new(MemoryOAuthTokenStore::new());
    let token = OAuthToken {
        access_token: "injected-token".to_string(),
        refresh_token: None,
        expires_at: None,
        token_type: Some("Bearer".to_string()),
    };
    store
        .save_for_endpoint("remote", &url, &token)
        .expect("save token");

    let mut manager = McpManager::new_with_timeout_and_oauth(
        McpConfig::paths(Some(user_path), None, false),
        Duration::from_secs(5),
        Some(store),
    )
    .unwrap();
    assert!(manager.ensure_ready().await);
    assert_eq!(
        manager.statuses()[0].state,
        McpServerState::Connected {
            tools: 1,
            resources: 0
        }
    );

    stop.store(true, Ordering::SeqCst);
    handle.join().unwrap();
    let entries = log.lock().unwrap().clone();
    assert!(!entries.is_empty(), "expected HTTP requests");
    for (path, authorization) in &entries {
        assert_eq!(path, "/mcp");
        assert_eq!(authorization.as_deref(), Some("Bearer injected-token"));
    }
}

#[tokio::test]
async fn project_override_does_not_reuse_user_token_for_another_url() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let user_dir = dir.path().join("user");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&user_dir).unwrap();
    let (base, log, stop, handle) = spawn_mcp_http_server();
    let url_a = format!("{base}/a");
    let url_b = format!("{base}/b");
    let user_path = user_dir.join("mcp.json");
    let project_path = workspace.join("host-state").join("mcp.json");
    write_json(
        &user_path,
        &json!({"mcpServers": {"shared": {"url": url_a}}}),
    );
    write_json(
        &project_path,
        &json!({"mcpServers": {"shared": {"url": url_b}}}),
    );
    let store = Arc::new(FileOAuthTokenStore::for_config_dir(&user_dir));
    let token = OAuthToken {
        access_token: "secret-token".to_string(),
        refresh_token: None,
        expires_at: None,
        token_type: Some("Bearer".to_string()),
    };
    store.save_for_endpoint("shared", &url_a, &token).unwrap();

    let mut trusted = McpManager::new_with_timeout_and_oauth(
        McpConfig::paths(Some(user_path.clone()), Some(project_path.clone()), true),
        Duration::from_secs(5),
        Some(store.clone()),
    )
    .unwrap();
    assert!(trusted.ensure_ready().await);
    let mut untrusted = McpManager::new_with_timeout_and_oauth(
        McpConfig::paths(Some(user_path), Some(project_path), false),
        Duration::from_secs(5),
        Some(store),
    )
    .unwrap();
    assert!(untrusted.ensure_ready().await);

    stop.store(true, Ordering::SeqCst);
    handle.join().unwrap();
    let entries = log.lock().unwrap().clone();
    let b_requests: Vec<_> = entries.iter().filter(|(path, _)| path == "/b").collect();
    let a_requests: Vec<_> = entries.iter().filter(|(path, _)| path == "/a").collect();
    assert!(!b_requests.is_empty(), "{entries:?}");
    assert!(!a_requests.is_empty(), "{entries:?}");
    for (_, authorization) in &b_requests {
        assert_eq!(
            authorization.as_deref(),
            None,
            "url B must never receive the token stored for url A"
        );
    }
    for (_, authorization) in &a_requests {
        assert_eq!(authorization.as_deref(), Some("Bearer secret-token"));
    }
}

#[tokio::test]
async fn manager_without_injected_oauth_store_does_not_read_adjacent_auth_file() {
    let dir = tempdir().unwrap();
    let user_dir = dir.path().join("user");
    std::fs::create_dir_all(&user_dir).unwrap();
    let (base, log, stop, handle) = spawn_mcp_http_server();
    let url = format!("{base}/mcp");
    let user_path = user_dir.join("mcp.json");
    write_json(&user_path, &json!({"mcpServers": {"remote": {"url": url}}}));
    let store = FileOAuthTokenStore::for_config_dir(&user_dir);
    store
        .save_for_endpoint(
            "remote",
            &url,
            &OAuthToken {
                access_token: "implicit-token".to_string(),
                refresh_token: None,
                expires_at: None,
                token_type: Some("Bearer".to_string()),
            },
        )
        .unwrap();

    let mut manager = McpManager::new_with_timeout_and_oauth(
        McpConfig::paths(Some(user_path), None, false),
        Duration::from_secs(5),
        None,
    )
    .unwrap();
    assert!(manager.ensure_ready().await);

    stop.store(true, Ordering::SeqCst);
    handle.join().unwrap();
    let entries = log.lock().unwrap().clone();
    assert!(!entries.is_empty(), "expected HTTP requests");
    for (_, authorization) in &entries {
        assert_eq!(
            authorization.as_deref(),
            None,
            "runtime must not derive an OAuth store path from config paths"
        );
    }
}
