use std::sync::Arc;

use loom_core::ErrorKind;
use loom_mcp::{
    HttpConfig, JsonFileOAuthTokenStore, McpClient, MemoryOAuthTokenStore, OAuthToken,
    OAuthTokenStore,
};
use serde_json::{Value, json};
use tempfile::tempdir;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

fn token(access: &str) -> OAuthToken {
    OAuthToken {
        access_token: access.into(),
        refresh_token: Some("refresh".into()),
        expires_at: Some(1_700_000_000),
        token_type: Some("Bearer".into()),
    }
}

#[test]
fn memory_token_store_saves_loads_clears_and_scopes_endpoints() {
    let store = MemoryOAuthTokenStore::new();
    assert!(store.load("server").is_none());

    let first = token("first");
    store.save("server", &first).unwrap();
    assert_eq!(store.load("server"), Some(first.clone()));
    assert_eq!(store.snapshot("server"), Some(first.clone()));
    assert!(
        store
            .load_for_endpoint("server", "https://a.example/mcp")
            .is_none()
    );

    let second = token("second");
    store
        .save_for_endpoint("server", "https://a.example/mcp", &second)
        .unwrap();
    assert_eq!(
        store.load_for_endpoint("server", "https://a.example/mcp"),
        Some(second.clone())
    );
    assert!(
        store
            .load_for_endpoint("server", "https://b.example/mcp")
            .is_none()
    );

    // Base saves preserve an existing endpoint binding (refresh path).
    let refreshed = token("refreshed");
    store.save("server", &refreshed).unwrap();
    assert_eq!(
        store.load_for_endpoint("server", "https://a.example/mcp"),
        Some(refreshed)
    );

    store.clear("server").unwrap();
    assert!(store.load("server").is_none());
    assert!(
        store
            .load_for_endpoint("server", "https://a.example/mcp")
            .is_none()
    );

    store.insert("seeded", token("seeded-token"));
    assert_eq!(store.load("seeded").unwrap().access_token, "seeded-token");
    store.insert_for_endpoint("scoped", "https://c.example", token("scoped-token"));
    assert_eq!(
        store
            .load_for_endpoint("scoped", "https://c.example")
            .unwrap()
            .access_token,
        "scoped-token"
    );
}

#[test]
fn json_file_token_store_persists_across_instances_atomically() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("nested").join("mcp-auth.json");
    let store = JsonFileOAuthTokenStore::new(&path);
    assert_eq!(store.path(), path.as_path());
    assert!(store.load("server").is_none());
    store.clear("server").unwrap();

    let first = token("first");
    store.save("server", &first).unwrap();
    assert!(path.exists());
    let contents = std::fs::read_to_string(&path).unwrap();
    assert!(contents.ends_with('\n'));
    let document: Value = serde_json::from_str(&contents).unwrap();
    assert_eq!(document["server"]["access_token"], "first");
    assert_eq!(document["server"]["refresh_token"], "refresh");
    assert_eq!(document["server"]["expires_at"], 1_700_000_000u64);
    assert_eq!(document["server"]["token_type"], "Bearer");

    let files = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert_eq!(files, vec!["mcp-auth.json"]);

    let reopened = JsonFileOAuthTokenStore::new(&path);
    assert_eq!(reopened.load("server"), Some(first.clone()));
    assert!(
        reopened
            .load_for_endpoint("server", "https://a.example")
            .is_none()
    );

    let second = token("second");
    reopened
        .save_for_endpoint("server", "https://a.example/mcp", &second)
        .unwrap();
    assert_eq!(
        reopened.load_for_endpoint("server", "https://a.example/mcp"),
        Some(second.clone())
    );
    assert!(
        reopened
            .load_for_endpoint("server", "https://other.example/mcp")
            .is_none()
    );

    let refreshed = token("refreshed");
    reopened.save("server", &refreshed).unwrap();
    assert_eq!(
        reopened.load_for_endpoint("server", "https://a.example/mcp"),
        Some(refreshed)
    );

    reopened.save("other", &token("other-token")).unwrap();
    reopened.clear("server").unwrap();
    assert!(reopened.load("server").is_none());
    assert_eq!(reopened.load("other").unwrap().access_token, "other-token");
}

#[cfg(unix)]
#[test]
fn json_file_token_store_uses_private_file_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let path = dir.path().join("mcp-auth.json");
    let store = JsonFileOAuthTokenStore::new(&path);
    store.save("server", &token("secret")).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn json_file_token_store_reports_malformed_documents_fail_closed() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("mcp-auth.json");
    std::fs::write(&path, "not json").unwrap();
    let store = JsonFileOAuthTokenStore::new(&path);
    let error = store.load_checked("server").unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
    let error = store
        .load_for_endpoint_checked("server", "https://a.example/mcp")
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
    assert!(store.load("server").is_none());
    let error = store.save("server", &token("access")).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "not json");

    std::fs::write(&path, json!({"server": {"unexpected": true}}).to_string()).unwrap();
    let error = store.load_checked("server").unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
    let error = store.clear("server").unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
    assert!(store.load("server").is_none());
    let error = store.save("server", &token("access")).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
}

#[test]
fn json_file_token_store_treats_only_missing_files_as_no_token() {
    let dir = tempdir().unwrap();
    let missing = dir.path().join("absent").join("mcp-auth.json");
    let store = JsonFileOAuthTokenStore::new(&missing);
    assert_eq!(store.load_checked("server").unwrap(), None);
    assert_eq!(
        store
            .load_for_endpoint_checked("server", "https://a.example/mcp")
            .unwrap(),
        None
    );

    // A path that exists but cannot be read as a credential file is an error,
    // not "no token": using a directory deterministically fails every read.
    let unreadable = dir.path().join("auth-dir");
    std::fs::create_dir(&unreadable).unwrap();
    let store = JsonFileOAuthTokenStore::new(&unreadable);
    let error = store.load_checked("server").unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
    let error = store
        .load_for_endpoint_checked("server", "https://a.example/mcp")
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
    let error = store.save("server", &token("access")).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
    let error = store.clear("server").unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
}

#[tokio::test]
async fn http_transport_fails_closed_when_token_file_is_corrupt() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("mcp-auth.json");
    std::fs::write(&path, "not json").unwrap();
    let store = Arc::new(JsonFileOAuthTokenStore::new(&path));
    let error = match McpClient::connect_http(
        HttpConfig::new("https://mcp.invalid/mcp").with_oauth(store, "demo"),
    )
    .await
    {
        Ok(_) => panic!("corrupt token file must fail the HTTP connect"),
        Err(error) => error,
    };
    assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
    assert!(error.message.contains("mcp-auth.json"), "{error:?}");
}

struct OAuthHandler {
    seen_authorization: Arc<std::sync::Mutex<Vec<Option<String>>>>,
}

impl Respond for OAuthHandler {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let authorization = request
            .headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        self.seen_authorization.lock().unwrap().push(authorization);
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let method = body["method"].as_str().unwrap_or("");
        match method {
            "initialize" => ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": body["id"],
                "result": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "serverInfo": {"name": "demo", "version": "1"},
                }
            })),
            "notifications/initialized" => ResponseTemplate::new(202),
            "tools/list" => ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": body["id"],
                "result": {"tools": []}
            })),
            _ => ResponseTemplate::new(400),
        }
    }
}

#[tokio::test]
async fn json_file_token_store_injects_bearer_header_scoped_to_endpoint() {
    let dir = tempdir().unwrap();
    let auth_path = dir.path().join("mcp-auth.json");
    let store = Arc::new(JsonFileOAuthTokenStore::new(&auth_path));

    let server = MockServer::start().await;
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(OAuthHandler {
            seen_authorization: seen.clone(),
        })
        .mount(&server)
        .await;

    let endpoint = format!("{}/mcp", server.uri());
    store
        .save_for_endpoint("demo", &endpoint, &token("file-token"))
        .unwrap();
    let client =
        McpClient::connect_http(HttpConfig::new(&endpoint).with_oauth(store.clone(), "demo"))
            .await
            .unwrap();
    client.list_tools().await.unwrap();

    let seen_requests = seen.lock().unwrap().clone();
    assert_eq!(seen_requests.len(), 3, "{seen_requests:?}");
    for authorization in seen_requests {
        assert_eq!(authorization.as_deref(), Some("Bearer file-token"));
    }

    // Same token entry does not authenticate a different endpoint.
    let other = MockServer::start().await;
    let other_seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(OAuthHandler {
            seen_authorization: other_seen.clone(),
        })
        .mount(&other)
        .await;
    let other_endpoint = format!("{}/mcp", other.uri());
    let client =
        McpClient::connect_http(HttpConfig::new(&other_endpoint).with_oauth(store, "demo"))
            .await
            .unwrap();
    client.list_tools().await.unwrap();
    let seen_requests = other_seen.lock().unwrap().clone();
    assert_eq!(seen_requests.len(), 3, "{seen_requests:?}");
    for authorization in seen_requests {
        assert_eq!(authorization, None);
    }

    // Store works with injected custom headers as well.
    let custom_seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let third = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(header("x-extra", "yes"))
        .respond_with(OAuthHandler {
            seen_authorization: custom_seen.clone(),
        })
        .mount(&third)
        .await;
    let third_endpoint = format!("{}/mcp", third.uri());
    let file_store = Arc::new(JsonFileOAuthTokenStore::new(&auth_path));
    file_store
        .save_for_endpoint("demo", &third_endpoint, &token("third-token"))
        .unwrap();
    let client = McpClient::connect_http(
        HttpConfig::new(&third_endpoint)
            .with_header("x-extra", "yes")
            .with_oauth(file_store, "demo"),
    )
    .await
    .unwrap();
    client.list_tools().await.unwrap();
    let seen_requests = custom_seen.lock().unwrap().clone();
    assert_eq!(seen_requests.len(), 3, "{seen_requests:?}");
    for authorization in seen_requests {
        assert_eq!(authorization.as_deref(), Some("Bearer third-token"));
    }
}
