use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use loom_coding_agent::mcp::{
    FileOAuthTokenStore, McpManager, McpServerConfig, McpServerState, add_user_server,
    load_mcp_config, load_mcp_file, project_mcp_config_path, remove_user_server,
    set_user_server_disabled, user_mcp_config_path, validate_server_config,
};
use loom_core::ErrorKind;
use loom_mcp::{OAuthToken, OAuthTokenStore};
use serde_json::{Value, json};
use tempfile::tempdir;

fn write_json(path: &std::path::Path, value: &Value) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
}

fn command_config(command: &str) -> McpServerConfig {
    McpServerConfig {
        command: Some(command.to_string()),
        args: vec!["--serve".to_string()],
        env: BTreeMap::from([("TOKEN".to_string(), "abc".to_string())]),
        url: None,
        headers: BTreeMap::new(),
        disabled: false,
        trust_annotations: false,
        ..McpServerConfig::default()
    }
}

#[test]
fn missing_files_yield_no_servers() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let settings = load_mcp_config(&workspace, &dir.path().join("user"), true).unwrap();
    assert!(settings.servers.is_empty());
    assert_eq!(
        load_mcp_file(&dir.path().join("absent.json")).unwrap(),
        None
    );
}

#[test]
fn loads_stdio_and_http_entries_with_fields() {
    let dir = tempdir().unwrap();
    let path = user_mcp_config_path(dir.path());
    write_json(
        &path,
        &json!({
            "mcpServers": {
                "local": {
                    "command": "python3",
                    "args": ["server.py"],
                    "env": {"K": "V"}
                },
                "remote": {
                    "url": "https://example.invalid/mcp",
                    "headers": {"Authorization": "Bearer t"}
                },
                "off": {
                    "command": "false",
                    "disabled": true
                }
            }
        }),
    );
    let settings = load_mcp_file(&path).unwrap().unwrap();
    assert_eq!(settings.servers.len(), 3);
    let local = &settings.servers["local"];
    assert_eq!(local.command.as_deref(), Some("python3"));
    assert_eq!(local.args, vec!["server.py"]);
    assert_eq!(local.env.get("K").map(String::as_str), Some("V"));
    assert_eq!(local.url, None);
    assert!(!local.disabled);
    let remote = &settings.servers["remote"];
    assert_eq!(remote.url.as_deref(), Some("https://example.invalid/mcp"));
    assert_eq!(
        remote.headers.get("Authorization").map(String::as_str),
        Some("Bearer t")
    );
    assert!(settings.servers["off"].disabled);
}

#[test]
fn user_and_project_merge_with_project_precedence_only_when_trusted() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let user_dir = dir.path().join("user");
    write_json(
        &user_mcp_config_path(&user_dir),
        &json!({
            "mcpServers": {
                "shared": {"command": "user-shared"},
                "user-only": {"command": "user-only"},
                "project-disables": {"command": "user-keep"}
            }
        }),
    );
    write_json(
        &project_mcp_config_path(&workspace),
        &json!({
            "mcpServers": {
                "shared": {"url": "https://project.invalid/mcp"},
                "project-only": {"command": "project-only"},
                "project-disables": {"command": "override", "disabled": true}
            }
        }),
    );

    let untrusted = load_mcp_config(&workspace, &user_dir, false).unwrap();
    assert_eq!(untrusted.servers.len(), 3);
    assert_eq!(
        untrusted.servers["shared"].command.as_deref(),
        Some("user-shared")
    );
    assert!(!untrusted.servers.contains_key("project-only"));

    let trusted = load_mcp_config(&workspace, &user_dir, true).unwrap();
    assert_eq!(trusted.servers.len(), 4);
    assert_eq!(
        trusted.servers["shared"].url.as_deref(),
        Some("https://project.invalid/mcp")
    );
    assert_eq!(trusted.servers["shared"].command, None);
    assert_eq!(
        trusted.servers["project-only"].command.as_deref(),
        Some("project-only")
    );
    assert!(trusted.servers["project-disables"].disabled);
    assert_eq!(
        trusted.servers["project-disables"].command.as_deref(),
        Some("override")
    );
}

#[test]
fn malformed_files_and_entries_fail_with_path_and_name() {
    let dir = tempdir().unwrap();
    let path = user_mcp_config_path(dir.path());

    std::fs::write(&path, "{not json").unwrap();
    let error = load_mcp_file(&path).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains(&path.display().to_string()));
    assert!(error.message.contains("failed to parse MCP config"));

    write_json(&path, &json!({"mcpServers": []}));
    let error = load_mcp_file(&path).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("mcpServers"));

    write_json(&path, &json!({"mcpServers": {"bad": "not-an-object"}}));
    let error = load_mcp_file(&path).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("bad"));
    assert!(error.message.contains(&path.display().to_string()));

    write_json(
        &path,
        &json!({"mcpServers": {"bad-args": {"command": "x", "args": "nope"}}}),
    );
    let error = load_mcp_file(&path).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("bad-args"));
    assert!(error.message.contains(&path.display().to_string()));

    write_json(
        &path,
        &json!({"mcpServers": {"bad-env": {"command": "x", "env": {"K": 1}}}}),
    );
    let error = load_mcp_file(&path).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("bad-env"));
}

#[test]
fn entry_requires_exactly_one_of_command_or_url() {
    let dir = tempdir().unwrap();
    let path = user_mcp_config_path(dir.path());
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    write_json(&path, &json!({"mcpServers": {"neither": {"args": ["x"]}}}));
    let error = load_mcp_config(&workspace, dir.path(), false).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("neither"));
    assert!(error.message.contains(&path.display().to_string()));
    assert!(error.message.contains("command"));
    assert!(error.message.contains("url"));

    write_json(&path, &json!({"mcpServers": {"blank": {"command": "  "}}}));
    let error = load_mcp_config(&workspace, dir.path(), false).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("blank"));

    write_json(
        &path,
        &json!({"mcpServers": {"both": {"command": "x", "url": "https://a"}}}),
    );
    let error = load_mcp_config(&workspace, dir.path(), false).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("both"));

    let config = McpServerConfig::default();
    let error = validate_server_config(&path, "manual", &config).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("manual"));
}

#[test]
fn add_replace_remove_user_servers_preserves_other_content() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("nested").join("mcp.json");
    write_json(
        &path,
        &json!({
            "mcpServers": {"keep": {"command": "keep"}},
            "other": {"note": "preserved"}
        }),
    );

    let replaced = add_user_server(&path, "demo", &command_config("demo-bin")).unwrap();
    assert!(!replaced);
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(raw["other"]["note"], "preserved");
    assert_eq!(raw["mcpServers"]["keep"]["command"], "keep");
    assert_eq!(raw["mcpServers"]["demo"]["command"], "demo-bin");
    assert_eq!(raw["mcpServers"]["demo"]["args"], json!(["--serve"]));
    assert_eq!(raw["mcpServers"]["demo"]["env"]["TOKEN"], "abc");
    assert!(raw["mcpServers"]["demo"].get("disabled").is_none());
    // Writes are pretty JSON with a trailing newline, and no temp files remain.
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.ends_with("\n"), "{text}");
    assert!(text.contains("\n  "), "{text}");
    let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    let replaced =
        add_user_server(&path, "demo", &McpServerConfig::url("https://x.invalid")).unwrap();
    assert!(replaced);
    let settings = load_mcp_file(&path).unwrap().unwrap();
    assert_eq!(
        settings.servers["demo"].url.as_deref(),
        Some("https://x.invalid")
    );
    assert_eq!(settings.servers["demo"].command, None);
    assert!(settings.servers.contains_key("keep"));

    assert!(!remove_user_server(&path, "missing").unwrap());
    assert!(remove_user_server(&path, "demo").unwrap());
    assert!(!remove_user_server(&path, "demo").unwrap());
    let settings = load_mcp_file(&path).unwrap().unwrap();
    assert!(settings.servers.contains_key("keep"));
    assert!(!settings.servers.contains_key("demo"));
}

#[test]
fn add_creates_missing_directory_and_remove_missing_file_is_noop() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("deep").join("config").join("mcp.json");
    assert!(!remove_user_server(&path, "anything").unwrap());
    assert!(!add_user_server(&path, "one", &command_config("one-bin")).unwrap());
    assert!(path.exists());
    let settings = load_mcp_file(&path).unwrap().unwrap();
    assert_eq!(settings.servers["one"].command.as_deref(), Some("one-bin"));
}

#[test]
fn disable_enable_edit_user_file_and_copy_project_fallback() {
    let dir = tempdir().unwrap();
    let path = user_mcp_config_path(dir.path());
    write_json(
        &path,
        &json!({"mcpServers": {"demo": {"command": "demo-bin"}}}),
    );

    let created = set_user_server_disabled(&path, "demo", true, None).unwrap();
    assert!(!created);
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(raw["mcpServers"]["demo"]["disabled"], true);
    assert_eq!(raw["mcpServers"]["demo"]["command"], "demo-bin");

    let created = set_user_server_disabled(&path, "demo", false, None).unwrap();
    assert!(!created);
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(raw["mcpServers"]["demo"].get("disabled").is_none());
    assert_eq!(raw["mcpServers"]["demo"]["command"], "demo-bin");

    // A project-only entry is copied into the user file to take effect.
    let fallback = command_config("project-bin");
    let created = set_user_server_disabled(&path, "from-project", true, Some(&fallback)).unwrap();
    assert!(created);
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(raw["mcpServers"]["from-project"]["command"], "project-bin");
    assert_eq!(raw["mcpServers"]["from-project"]["disabled"], true);

    let created = set_user_server_disabled(&path, "from-project", false, Some(&fallback)).unwrap();
    assert!(!created);
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(raw["mcpServers"]["from-project"].get("disabled").is_none());

    let error = set_user_server_disabled(&path, "unknown", true, None).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("unknown"));
}

#[test]
fn manager_rejects_malformed_config_at_construction() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let path = user_mcp_config_path(dir.path());
    std::fs::write(&path, "[]").unwrap();
    let error = match McpManager::new(&workspace, dir.path(), false) {
        Ok(_) => panic!("malformed config must fail construction"),
        Err(error) => error,
    };
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains(&path.display().to_string()));
}

#[test]
fn manager_with_no_servers_reports_empty_state() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let manager = McpManager::new(&workspace, dir.path(), false).unwrap();
    assert!(manager.settings().servers.is_empty());
    assert!(manager.tools().is_empty());
    assert!(manager.groups().is_empty());
    assert!(manager.statuses().is_empty());
    let text = manager.status_text();
    assert!(text.contains("no MCP servers configured"), "{text}");
    assert!(text.contains("mcp.json"), "{text}");
}

#[test]
fn manager_status_lists_disabled_servers_without_connecting() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    write_json(
        &user_mcp_config_path(dir.path()),
        &json!({"mcpServers": {"off": {"command": "never-runs", "disabled": true}}}),
    );
    let manager = McpManager::new(&workspace, dir.path(), false).unwrap();
    assert_eq!(manager.statuses().len(), 1);
    assert!(manager.statuses()[0].disabled);
    assert_eq!(manager.statuses()[0].state, McpServerState::Pending);
    assert_eq!(manager.status_text(), "off: disabled");
}

#[test]
fn file_oauth_token_store_roundtrips_and_clears() {
    let dir = tempdir().unwrap();
    let store = FileOAuthTokenStore::for_config_dir(dir.path());
    assert_eq!(store.path(), dir.path().join("mcp-auth.json"));
    assert_eq!(store.load("srv"), None);

    let token = OAuthToken {
        access_token: "access-1".to_string(),
        refresh_token: Some("refresh-1".to_string()),
        expires_at: Some(12345),
        token_type: Some("Bearer".to_string()),
    };
    store.save("srv", &token).unwrap();
    assert_eq!(store.load("srv"), Some(token.clone()));
    let second = OAuthToken {
        access_token: "access-2".to_string(),
        refresh_token: None,
        expires_at: None,
        token_type: None,
    };
    store.save("other", &second).unwrap();
    assert_eq!(store.load("srv"), Some(token.clone()));
    assert_eq!(store.load("other"), Some(second));

    let raw: Value = serde_json::from_str(&std::fs::read_to_string(store.path()).unwrap()).unwrap();
    assert_eq!(raw["srv"]["access_token"], "access-1");

    store.clear("srv").unwrap();
    assert_eq!(store.load("srv"), None);
    assert!(store.load("other").is_some());

    std::fs::write(store.path(), "{bad").unwrap();
    assert_eq!(store.load("other"), None);
    let error = store.save("other", &token).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
}

#[test]
fn file_oauth_token_store_binds_tokens_to_endpoint() {
    let dir = tempdir().unwrap();
    let store = FileOAuthTokenStore::for_config_dir(dir.path());
    let token = OAuthToken {
        access_token: "endpoint-token".to_string(),
        refresh_token: None,
        expires_at: None,
        token_type: Some("Bearer".to_string()),
    };
    store
        .save_for_endpoint("shared", "https://a.example/mcp", &token)
        .unwrap();
    assert_eq!(
        store.load_for_endpoint("shared", "https://a.example/mcp"),
        Some(token.clone())
    );
    assert_eq!(
        store.load_for_endpoint("shared", "https://b.example/mcp"),
        None
    );
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(store.path()).unwrap()).unwrap();
    assert_eq!(raw["shared"]["access_token"], "endpoint-token");
    assert_eq!(raw["shared"]["endpoint"], "https://a.example/mcp");

    // A legacy entry without a bound endpoint is never returned for a URL.
    store.save("legacy", &token).unwrap();
    assert_eq!(store.load("legacy"), Some(token.clone()));
    assert_eq!(
        store.load_for_endpoint("legacy", "https://a.example/mcp"),
        None
    );
}

#[test]
fn file_oauth_token_store_save_preserves_endpoint_binding() {
    let dir = tempdir().unwrap();
    let store = FileOAuthTokenStore::for_config_dir(dir.path());
    let first = OAuthToken {
        access_token: "first".to_string(),
        refresh_token: None,
        expires_at: None,
        token_type: Some("Bearer".to_string()),
    };
    let refreshed = OAuthToken {
        access_token: "refreshed".to_string(),
        refresh_token: Some("refresh-2".to_string()),
        expires_at: Some(999),
        token_type: Some("Bearer".to_string()),
    };
    store
        .save_for_endpoint("shared", "https://a.example/mcp", &first)
        .unwrap();
    store.save("shared", &refreshed).unwrap();
    assert_eq!(
        store.load_for_endpoint("shared", "https://a.example/mcp"),
        Some(refreshed.clone())
    );
    assert_eq!(
        store.load_for_endpoint("shared", "https://b.example/mcp"),
        None
    );
}

#[test]
fn mcp_url_requires_https_or_loopback_http() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let path = user_mcp_config_path(dir.path());
    for bad in [
        "http://example.com/mcp",
        "http://localhost.evil.com/mcp",
        "ws://localhost/mcp",
        "ftp://localhost/mcp",
        "not-a-url",
    ] {
        write_json(&path, &json!({"mcpServers": {"bad": {"url": bad}}}));
        let error = load_mcp_config(&workspace, dir.path(), false).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "url {bad}");
        assert!(error.message.contains("bad"), "{}", error.message);
        assert!(
            error.message.contains("https") || error.message.contains("url"),
            "{}",
            error.message
        );
    }
    for good in [
        "https://example.com/mcp",
        "http://localhost:8080/mcp",
        "http://127.0.0.1:9000/mcp",
        "http://[::1]:9000/mcp",
    ] {
        write_json(&path, &json!({"mcpServers": {"good": {"url": good}}}));
        assert!(
            load_mcp_config(&workspace, dir.path(), false).is_ok(),
            "url {good} should be accepted"
        );
    }
    let error = validate_server_config(
        &path,
        "manual",
        &McpServerConfig::url("http://plain.example/mcp"),
    )
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("manual"));
    assert!(
        add_user_server(
            &path,
            "added",
            &McpServerConfig::url("http://plain.example/mcp")
        )
        .is_err()
    );
}

#[cfg(unix)]
#[test]
fn file_oauth_token_store_writes_private_file_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let store = FileOAuthTokenStore::for_config_dir(dir.path());
    let token = OAuthToken {
        access_token: "secret".to_string(),
        refresh_token: None,
        expires_at: None,
        token_type: None,
    };
    store.save("srv", &token).unwrap();
    let mode = std::fs::metadata(store.path())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "mcp-auth.json must be private, got {mode:o}");

    std::fs::set_permissions(store.path(), std::fs::Permissions::from_mode(0o644)).unwrap();
    store.save("other", &token).unwrap();
    let mode = std::fs::metadata(store.path())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        mode, 0o600,
        "rewritten mcp-auth.json must be private, got {mode:o}"
    );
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
                    // Accepted sockets can inherit nonblocking mode on some
                    // platforms; the per-connection reader expects blocking I/O
                    // with a read timeout.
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
async fn project_override_does_not_reuse_user_token_for_another_url() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let user_dir = dir.path().join("user");
    std::fs::create_dir_all(&user_dir).unwrap();
    let (base, log, stop, handle) = spawn_mcp_http_server();
    let url_a = format!("{base}/a");
    let url_b = format!("{base}/b");
    write_json(
        &user_mcp_config_path(&user_dir),
        &json!({"mcpServers": {"shared": {"url": url_a}}}),
    );
    write_json(
        &project_mcp_config_path(&workspace),
        &json!({"mcpServers": {"shared": {"url": url_b}}}),
    );
    let store = FileOAuthTokenStore::for_config_dir(&user_dir);
    let token = OAuthToken {
        access_token: "secret-token".to_string(),
        refresh_token: None,
        expires_at: None,
        token_type: Some("Bearer".to_string()),
    };
    store.save_for_endpoint("shared", &url_a, &token).unwrap();

    // Trusted project config overrides the same server name with url B.
    let mut trusted =
        McpManager::new_with_timeout(&workspace, &user_dir, true, Duration::from_secs(5)).unwrap();
    assert!(trusted.ensure_ready().await);
    // Untrusted config keeps the user's url A.
    let mut untrusted =
        McpManager::new_with_timeout(&workspace, &user_dir, false, Duration::from_secs(5)).unwrap();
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
