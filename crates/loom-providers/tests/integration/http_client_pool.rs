use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use futures::StreamExt;
use loom_core::{ErrorKind, Message, ModelEvent, ModelRequest};
use loom_providers::{
    AuthProvider, CatalogCacheState, MemoryCredentialStore, ModelCatalog, ModelDiscoveryConfig,
    OAuthConfig, OAuthToken, ProviderAuth, ProviderConfig, ProviderFactory, ProviderSpec,
    TransportConfig, WireApi, discover_models,
};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ANTHROPIC_OK_SSE: &str = concat!(
    "event: message_start\n",
    "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
    "event: content_block_start\n",
    "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"ok\"}}\n\n",
    "event: content_block_stop\n",
    "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    "event: message_delta\n",
    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
    "event: message_stop\n",
    "data: {\"type\":\"message_stop\"}\n\n",
);

const OPENAI_OK_SSE: &str = concat!(
    "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n",
);

struct KeepAliveServer {
    addr: String,
    accepted_connections: Arc<AtomicUsize>,
    handled_requests: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl KeepAliveServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let addr = format!("http://{}", listener.local_addr().expect("local addr"));
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");
        let accepted_connections = Arc::new(AtomicUsize::new(0));
        let handled_requests = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let accepted_clone = accepted_connections.clone();
        let handled_clone = handled_requests.clone();
        let stop_clone = stop.clone();

        let handle = std::thread::spawn(move || {
            let mut conn_handles = Vec::new();
            while !stop_clone.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        accepted_clone.fetch_add(1, Ordering::SeqCst);
                        let handled = handled_clone.clone();
                        let stop = stop_clone.clone();
                        conn_handles.push(std::thread::spawn(move || {
                            serve_keep_alive_connection(stream, &handled, &stop);
                        }));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for conn in conn_handles {
                let _ = conn.join();
            }
        });

        Self {
            addr,
            accepted_connections,
            handled_requests,
            stop,
            handle: Some(handle),
        }
    }

    fn uri(&self) -> &str {
        &self.addr
    }

    fn accepted(&self) -> usize {
        self.accepted_connections.load(Ordering::SeqCst)
    }

    fn handled(&self) -> usize {
        self.handled_requests.load(Ordering::SeqCst)
    }
}

impl Drop for KeepAliveServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve_keep_alive_connection(
    mut stream: TcpStream,
    handled_requests: &AtomicUsize,
    stop: &AtomicBool,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let _ = stream.set_nonblocking(false);
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];

    while !stop.load(Ordering::Relaxed) {
        let Some(header_end) = find_header_end(&buf) else {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    continue;
                }
                Err(err)
                    if err.kind() == std::io::ErrorKind::WouldBlock
                        || err.kind() == std::io::ErrorKind::TimedOut =>
                {
                    continue;
                }
                Err(_) => break,
            }
        };

        let header_bytes = &buf[..header_end];
        let header_text = String::from_utf8_lossy(header_bytes);
        let request_line = header_text.lines().next().unwrap_or("");
        let req_path = request_line
            .split_whitespace()
            .nth(1)
            .unwrap_or("/")
            .to_string();
        let content_length = parse_content_length(&header_text);
        let total_len = header_end + 4 + content_length;

        while buf.len() < total_len && !stop.load(Ordering::Relaxed) {
            match stream.read(&mut chunk) {
                Ok(0) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(err)
                    if err.kind() == std::io::ErrorKind::WouldBlock
                        || err.kind() == std::io::ErrorKind::TimedOut =>
                {
                    continue;
                }
                Err(_) => return,
            }
        }
        if buf.len() < total_len {
            return;
        }
        buf.drain(..total_len);
        handled_requests.fetch_add(1, Ordering::SeqCst);

        let (content_type, body) = match req_path.as_str() {
            "/v1/messages" => ("text/event-stream", ANTHROPIC_OK_SSE),
            "/catalog.json" => ("application/json", r#"{"models":[]}"#),
            "/v1/models" => (
                "application/json",
                r#"{"data":[{"id":"demo-model","context_window":8192}]}"#,
            ),
            "/oauth/token" => (
                "application/json",
                r#"{"access_token":"refreshed-tok","expires_in":3600}"#,
            ),
            _ => ("text/plain", "not found"),
        };
        let status = if content_type == "text/plain" {
            "404 Not Found"
        } else {
            "200 OK"
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
            body.len()
        );
        if stream.write_all(response.as_bytes()).is_err() {
            break;
        }
        let _ = stream.flush();
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

fn parse_content_length(headers: &str) -> usize {
    headers
        .lines()
        .skip(1)
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.trim().eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0)
}

#[tokio::test]
async fn default_shared_client_reuses_keep_alive_connection_across_providers_catalog_auth_and_discovery()
 {
    let server = KeepAliveServer::start();
    let factory = ProviderFactory::builtin();

    let spec_a = ProviderSpec::new(
        ProviderConfig::new("anth-a", WireApi::AnthropicMessages).with_base_url(server.uri()),
    )
    .with_api_key("sk-test");
    let provider_a = factory.build(&spec_a).expect("build provider A");
    let events_a: Vec<ModelEvent> = provider_a
        .stream(ModelRequest {
            model: "claude-sonnet-4-5".into(),
            messages: vec![Message::user("first")],
            ..Default::default()
        })
        .collect()
        .await;
    assert!(matches!(events_a.last(), Some(ModelEvent::Message(_))));

    // Setting only stream_idle_timeout leaves client-level timeouts unchanged,
    // so the provider still shares the process-default connection pool.
    let spec_b = ProviderSpec::new(
        ProviderConfig::new("anth-b", WireApi::AnthropicMessages).with_base_url(server.uri()),
    )
    .with_api_key("sk-test")
    .with_stream_idle_timeout(Duration::from_secs(15));
    let provider_b = factory.build(&spec_b).expect("build provider B");
    let events_b: Vec<ModelEvent> = provider_b
        .stream(ModelRequest {
            model: "claude-sonnet-4-5".into(),
            messages: vec![Message::user("second")],
            ..Default::default()
        })
        .collect()
        .await;
    assert!(matches!(events_b.last(), Some(ModelEvent::Message(_))));

    let mut catalog = ModelCatalog::new();
    let mut cache_state = CatalogCacheState::default();
    catalog
        .refresh_from_url_default(&format!("{}/catalog.json", server.uri()), &mut cache_state)
        .await
        .expect("catalog refresh succeeds");

    let discovered = discover_models(
        server.uri(),
        Some("sk-test"),
        &ModelDiscoveryConfig {
            enabled: true,
            timeout: Duration::from_secs(5),
        },
    )
    .await
    .expect("model discovery succeeds");
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].id, "demo-model");

    let store = Arc::new(MemoryCredentialStore::new());
    store.insert(
        "demo-oauth",
        OAuthToken {
            access_token: "expired".into(),
            refresh_token: Some("refresh-1".into()),
            expires_at_ms: Some(1),
            token_type: Some("Bearer".into()),
        },
    );
    let auth = ProviderAuth::oauth(
        OAuthConfig::new(format!("{}/oauth/token", server.uri()), "demo-oauth"),
        store.clone(),
    );
    assert!(
        auth.on_unauthorized()
            .await
            .expect("oauth refresh succeeds")
    );
    assert_eq!(
        store.snapshot("demo-oauth").expect("stored").access_token,
        "refreshed-tok"
    );

    assert_eq!(server.handled(), 5);
    assert_eq!(
        server.accepted(),
        1,
        "expected all default HTTP callers to reuse one keep-alive TCP connection"
    );
}

#[tokio::test]
async fn custom_transport_config_request_timeout_is_honored() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(400))
                .insert_header("content-type", "text/event-stream")
                .set_body_string(OPENAI_OK_SSE),
        )
        .mount(&server)
        .await;

    let spec = ProviderSpec::new(
        ProviderConfig::new("slow-endpoint", WireApi::OpenAiChat).with_base_url(server.uri()),
    )
    .with_api_key("sk-test")
    .with_transport_config(TransportConfig {
        connect_timeout: None,
        request_timeout: Some(Duration::from_millis(80)),
        stream_idle_timeout: None,
    });
    let provider = ProviderFactory::builtin()
        .build(&spec)
        .expect("build provider with custom request timeout");
    let events: Vec<ModelEvent> = provider
        .stream(ModelRequest {
            model: "gpt-4o".into(),
            messages: vec![Message::user("hi")],
            ..Default::default()
        })
        .collect()
        .await;

    match events.as_slice() {
        [ModelEvent::Error(error)] => assert_eq!(error.kind, ErrorKind::Timeout),
        other => panic!("expected timeout error, got {other:?}"),
    }
}

#[tokio::test]
async fn explicit_provider_spec_client_overrides_default_shared_client() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("x-secondary-host-client", "injected"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(OPENAI_OK_SSE),
        )
        .expect(1)
        .mount(&server)
        .await;

    let mut default_headers = reqwest::header::HeaderMap::new();
    default_headers.insert(
        "x-secondary-host-client",
        reqwest::header::HeaderValue::from_static("injected"),
    );
    let custom_client = reqwest::Client::builder()
        .default_headers(default_headers)
        .build()
        .expect("build custom client");

    // Injected client takes precedence even when TransportConfig specifies a
    // short request timeout that would otherwise trigger.
    let spec = ProviderSpec::new(
        ProviderConfig::new("secondary-host", WireApi::OpenAiChat).with_base_url(server.uri()),
    )
    .with_api_key("sk-test")
    .with_transport_config(TransportConfig {
        connect_timeout: None,
        request_timeout: Some(Duration::from_millis(1)),
        stream_idle_timeout: None,
    })
    .with_client(custom_client);

    let provider = ProviderFactory::builtin()
        .build(&spec)
        .expect("build provider with injected client");
    let events: Vec<ModelEvent> = provider
        .stream(ModelRequest {
            model: "gpt-4o".into(),
            messages: vec![Message::user("hi")],
            ..Default::default()
        })
        .collect()
        .await;
    assert!(matches!(events.last(), Some(ModelEvent::Message(_))));
}
