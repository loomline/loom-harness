use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use loom_core::ContentBlock;
use loom_mcp::{HttpConfig, McpClient, ProgressSink};
use serde_json::{Value, json};

struct Request {
    method: String,
    body: Value,
}

fn read_request(stream: &mut TcpStream) -> Request {
    let mut buf = Vec::new();
    let mut temp = [0u8; 4096];
    let header_end = loop {
        let read = stream.read(&mut temp).expect("read request headers");
        assert!(read > 0, "client closed before sending headers");
        buf.extend_from_slice(&temp[..read]);
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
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
        let read = stream.read(&mut temp).expect("read request body");
        assert!(read > 0, "client closed while sending body");
        buf.extend_from_slice(&temp[..read]);
    }
    let body: Value =
        serde_json::from_slice(&buf[header_end..header_end + content_length]).expect("json body");
    let method = body["method"].as_str().unwrap_or("").to_string();
    Request { method, body }
}

fn write_json_response(stream: &mut TcpStream, id: &Value, result: Value) {
    let body = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
    .expect("write json response");
    stream.flush().expect("flush json response");
}

fn write_accepted(stream: &mut TcpStream) {
    write!(
        stream,
        "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .expect("write 202");
    stream.flush().expect("flush 202");
}

fn write_sse_headers(stream: &mut TcpStream) {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
    )
    .expect("write sse headers");
    stream.flush().expect("flush sse headers");
}

fn write_chunk(stream: &mut TcpStream, data: &str) {
    write!(stream, "{:x}\r\n{}\r\n", data.len(), data).expect("write chunk");
    stream.flush().expect("flush chunk");
}

fn initialize_result() -> Value {
    json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "serverInfo": {"name": "demo", "version": "1.0.0"},
    })
}

#[tokio::test]
async fn http_sse_accepts_cr_only_framing() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = thread::spawn(move || {
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().expect("accept");
            let request = read_request(&mut stream);
            match request.method.as_str() {
                "initialize" => {
                    write_json_response(&mut stream, &request.body["id"], initialize_result());
                }
                "notifications/initialized" => write_accepted(&mut stream),
                "tools/call" => {
                    write_sse_headers(&mut stream);
                    let progress = json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/progress",
                        "params": {"progressToken": "loom-progress-1", "progress": 1, "total": 2},
                    });
                    write_chunk(&mut stream, &format!("data: {progress}\r\r"));
                    let response = json!({
                        "jsonrpc": "2.0",
                        "id": request.body["id"],
                        "result": {"content": [{"type": "text", "text": "cr"}], "isError": false},
                    });
                    write_chunk(&mut stream, &format!("data: {response}\r\r"));
                    write!(stream, "0\r\n\r\n").expect("write terminating chunk");
                    stream.flush().expect("flush terminating chunk");
                }
                other => panic!("unexpected method {other}"),
            }
        }
    });

    let client = McpClient::connect_http(HttpConfig::new(format!("http://{addr}/mcp")))
        .await
        .expect("connect");
    let result = tokio::time::timeout(Duration::from_secs(3), client.call_tool("x", json!({})))
        .await
        .expect("call should complete")
        .expect("call result");
    assert_eq!(result.content, vec![ContentBlock::text("cr")]);
    server.join().expect("server thread");
}

#[tokio::test]
async fn http_sse_progress_reaches_sink_before_final_response_is_released() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (progress_tx, progress_rx) = mpsc::channel::<()>();
    let saw_progress = Arc::new(AtomicBool::new(false));
    let saw_progress_server = saw_progress.clone();
    let server = thread::spawn(move || {
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().expect("accept");
            let request = read_request(&mut stream);
            match request.method.as_str() {
                "initialize" => {
                    write_json_response(&mut stream, &request.body["id"], initialize_result());
                }
                "notifications/initialized" => write_accepted(&mut stream),
                "tools/call" => {
                    write_sse_headers(&mut stream);
                    write_chunk(
                        &mut stream,
                        "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progressToken\":\"loom-progress-1\",\"progress\":1,\"total\":2}}\n\n",
                    );
                    let saw = progress_rx.recv_timeout(Duration::from_millis(500)).is_ok();
                    saw_progress_server.store(saw, Ordering::SeqCst);
                    let response = json!({
                        "jsonrpc": "2.0",
                        "id": request.body["id"],
                        "result": {"content": [{"type": "text", "text": "done"}], "isError": false},
                    });
                    write_chunk(&mut stream, &format!("data: {response}\n\n"));
                    write!(stream, "0\r\n\r\n").expect("write terminating chunk");
                    stream.flush().expect("flush terminating chunk");
                }
                other => panic!("unexpected method {other}"),
            }
        }
    });

    let client = McpClient::connect_http(HttpConfig::new(format!("http://{addr}/mcp")))
        .await
        .expect("connect");
    let sink: ProgressSink = Arc::new(move |_params| {
        let _ = progress_tx.send(());
    });
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        client.call_tool_with_progress("x", json!({}), Some(sink)),
    )
    .await
    .expect("call should complete")
    .expect("call result");
    assert_eq!(result.content, vec![ContentBlock::text("done")]);
    assert!(
        saw_progress.load(Ordering::SeqCst),
        "progress must reach the sink before the server releases the final response"
    );
    server.join().expect("server thread");
}

#[tokio::test]
async fn http_sse_returns_as_soon_as_response_arrives_before_stream_eof() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let release_server = release.clone();
    let server = thread::spawn(move || {
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().expect("accept");
            let request = read_request(&mut stream);
            match request.method.as_str() {
                "initialize" => {
                    write_json_response(&mut stream, &request.body["id"], initialize_result());
                }
                "notifications/initialized" => write_accepted(&mut stream),
                "tools/call" => {
                    write_sse_headers(&mut stream);
                    let response = json!({
                        "jsonrpc": "2.0",
                        "id": request.body["id"],
                        "result": {"content": [{"type": "text", "text": "early"}], "isError": false},
                    });
                    write_chunk(&mut stream, &format!("data: {response}\n\n"));
                    // Hold the SSE stream open without EOF until the test
                    // releases it.
                    let (lock, condvar) = &*release_server;
                    let guard = lock.lock().unwrap();
                    let _ = condvar
                        .wait_timeout_while(guard, Duration::from_secs(5), |released| !*released)
                        .unwrap();
                }
                other => panic!("unexpected method {other}"),
            }
        }
    });

    let client = McpClient::connect_http(HttpConfig::new(format!("http://{addr}/mcp")))
        .await
        .expect("connect");
    let call =
        tokio::time::timeout(Duration::from_millis(500), client.call_tool("x", json!({}))).await;
    {
        let (lock, condvar) = &*release;
        *lock.lock().unwrap() = true;
        condvar.notify_all();
    }
    let result = call
        .expect("call must return before the SSE stream reaches EOF")
        .expect("call result");
    assert_eq!(result.content, vec![ContentBlock::text("early")]);
    server.join().expect("server thread");
}

#[tokio::test]
async fn http_sse_progress_extends_request_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = thread::spawn(move || {
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().expect("accept");
            let request = read_request(&mut stream);
            match request.method.as_str() {
                "initialize" => {
                    write_json_response(&mut stream, &request.body["id"], initialize_result());
                }
                "notifications/initialized" => write_accepted(&mut stream),
                "tools/call" => {
                    write_sse_headers(&mut stream);
                    for progress in 1..=5 {
                        thread::sleep(Duration::from_millis(40));
                        let event = json!({
                            "jsonrpc": "2.0",
                            "method": "notifications/progress",
                            "params": {
                                "progressToken": "loom-progress-1",
                                "progress": progress,
                                "total": 5,
                            },
                        });
                        write_chunk(&mut stream, &format!("data: {event}\n\n"));
                    }
                    let response = json!({
                        "jsonrpc": "2.0",
                        "id": request.body["id"],
                        "result": {"content": [{"type": "text", "text": "done"}], "isError": false},
                    });
                    write_chunk(&mut stream, &format!("data: {response}\n\n"));
                    write!(stream, "0\r\n\r\n").expect("write terminating chunk");
                    stream.flush().expect("flush terminating chunk");
                }
                other => panic!("unexpected method {other}"),
            }
        }
    });

    let config = HttpConfig::new(format!("http://{addr}/mcp"))
        .with_request_timeout(Duration::from_millis(120));
    let client = McpClient::connect_http(config).await.expect("connect");
    let sink: ProgressSink = Arc::new(|_| {});
    let started = std::time::Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        client.call_tool_with_progress("x", json!({}), Some(sink)),
    )
    .await
    .expect("progress must keep the stream alive")
    .expect("call result");
    assert_eq!(result.content, vec![ContentBlock::text("done")]);
    assert!(
        started.elapsed() >= Duration::from_millis(150),
        "call should outlive the original 120ms timeout, took {:?}",
        started.elapsed()
    );
    server.join().expect("server thread");
}

#[tokio::test]
async fn http_sse_answers_server_requests_via_shared_handler_with_session_headers() {
    type RecordedReply = (Value, Option<String>, Option<String>);
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let replies: Arc<Mutex<Vec<RecordedReply>>> = Arc::new(Mutex::new(Vec::new()));
    let replies_server = replies.clone();

    let server = thread::spawn(move || {
        // 1: initialize, 2: notifications/initialized, 3: tools/call (SSE),
        // 4..=6: POST replies for ping, roots/list, and unknown method.
        for _ in 0..6 {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = Vec::new();
            let mut temp = [0u8; 4096];
            let header_end = loop {
                let read = stream.read(&mut temp).expect("read request headers");
                assert!(read > 0);
                buf.extend_from_slice(&temp[..read]);
                if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
            let content_length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            let session_id = head.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("mcp-session-id")
                    .then(|| value.trim().to_string())
            });
            let proto_ver = head.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("mcp-protocol-version")
                    .then(|| value.trim().to_string())
            });
            while buf.len() < header_end + content_length {
                let read = stream.read(&mut temp).expect("read body");
                assert!(read > 0);
                buf.extend_from_slice(&temp[..read]);
            }
            let body: Value =
                serde_json::from_slice(&buf[header_end..header_end + content_length]).unwrap();
            let method = body.get("method").and_then(Value::as_str).unwrap_or("");
            match method {
                "initialize" => {
                    let reply =
                        json!({"jsonrpc": "2.0", "id": body["id"], "result": initialize_result()})
                            .to_string();
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess-sse-1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        reply.len(),
                        reply
                    )
                    .unwrap();
                    stream.flush().unwrap();
                }
                "notifications/initialized" => write_accepted(&mut stream),
                "tools/call" => {
                    write_sse_headers(&mut stream);
                    for req in [
                        json!({"jsonrpc": "2.0", "id": 10, "method": "ping"}),
                        json!({"jsonrpc": "2.0", "id": 11, "method": "roots/list"}),
                        json!({"jsonrpc": "2.0", "id": 12, "method": "custom/unknown"}),
                    ] {
                        write_chunk(&mut stream, &format!("data: {req}\n\n"));
                    }
                    let response = json!({
                        "jsonrpc": "2.0",
                        "id": body["id"],
                        "result": {"content": [{"type": "text", "text": "after-server-reqs"}], "isError": false},
                    });
                    write_chunk(&mut stream, &format!("data: {response}\n\n"));
                    write!(stream, "0\r\n\r\n").unwrap();
                    stream.flush().unwrap();
                }
                "" => {
                    replies_server
                        .lock()
                        .unwrap()
                        .push((body, session_id, proto_ver));
                    write_accepted(&mut stream);
                }
                other => panic!("unexpected method {other}"),
            }
        }
    });

    let client = McpClient::connect_http(HttpConfig::new(format!("http://{addr}/mcp")))
        .await
        .expect("connect");
    let result = tokio::time::timeout(Duration::from_secs(3), client.call_tool("x", json!({})))
        .await
        .expect("call completes")
        .expect("call result");
    assert_eq!(
        result.content,
        vec![ContentBlock::text("after-server-reqs")]
    );
    server.join().expect("server thread");

    let seen = replies.lock().unwrap();
    assert_eq!(seen.len(), 3, "{seen:?}");
    for (body, session, proto) in seen.iter() {
        assert_eq!(session.as_deref(), Some("sess-sse-1"));
        assert_eq!(proto.as_deref(), Some("2025-06-18"));
        match body["id"].as_u64() {
            Some(10) => assert_eq!(body["result"], json!({})),
            Some(11) => assert_eq!(body["result"], json!({"roots": []})),
            Some(12) => assert_eq!(body["error"]["code"], -32601),
            other => panic!("unexpected reply id {other:?}: {body}"),
        }
    }
}
