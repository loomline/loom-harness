use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use futures::FutureExt;
use futures::executor::block_on;
use loom_core::{CancellationToken, ErrorKind, ErrorPhase, ToolUpdateSender};
use serde_json::{Value, json};

use super::{MAX_ABANDONED_IDS, PendingRequest, RpcConnection};
use crate::protocol::RpcId;

struct PipeState {
    buffer: VecDeque<u8>,
    closed: bool,
}

struct PipeHandle {
    state: Mutex<PipeState>,
    signal: Condvar,
}

struct SharedReader {
    pipe: Arc<PipeHandle>,
}

struct SharedWriter {
    pipe: Arc<PipeHandle>,
}

impl Read for SharedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut state = self.pipe.state.lock().unwrap();
        loop {
            if !state.buffer.is_empty() {
                let count = state.buffer.len().min(buf.len());
                for slot in &mut buf[..count] {
                    *slot = state.buffer.pop_front().unwrap();
                }
                return Ok(count);
            }
            if state.closed {
                return Ok(0);
            }
            state = self.pipe.signal.wait(state).unwrap();
        }
    }
}

impl Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut state = self.pipe.state.lock().unwrap();
        if state.closed {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"));
        }
        state.buffer.extend(buf);
        self.pipe.signal.notify_all();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for SharedWriter {
    fn drop(&mut self) {
        let mut state = self.pipe.state.lock().unwrap();
        state.closed = true;
        self.pipe.signal.notify_all();
    }
}

struct PipePair {
    host_to_child: Arc<PipeHandle>,
    child_to_host: Arc<PipeHandle>,
}

impl PipePair {
    fn new() -> Self {
        let make = || {
            Arc::new(PipeHandle {
                state: Mutex::new(PipeState {
                    buffer: VecDeque::new(),
                    closed: false,
                }),
                signal: Condvar::new(),
            })
        };
        Self {
            host_to_child: make(),
            child_to_host: make(),
        }
    }
}

struct Peer {
    reader: BufReader<SharedReader>,
    writer: SharedWriter,
}

impl Peer {
    fn read_value(&mut self) -> Option<Value> {
        loop {
            let mut line = String::new();
            match self.reader.read_line(&mut line) {
                Ok(0) => return None,
                Ok(_) => {
                    if line.trim().is_empty() {
                        continue;
                    }
                    return Some(serde_json::from_str(&line).unwrap());
                }
                Err(_) => return None,
            }
        }
    }

    fn send(&mut self, value: &Value) {
        let line = serde_json::to_string(value).unwrap();
        self.send_raw(&line);
    }

    fn send_raw(&mut self, raw: &str) {
        let mut bytes = raw.as_bytes().to_vec();
        bytes.push(b'\n');
        self.writer.write_all(&bytes).unwrap();
        self.writer.flush().unwrap();
    }
}

fn duplex(max_message_bytes: usize) -> (RpcConnection, Peer) {
    let pipes = PipePair::new();
    let peer = Peer {
        reader: BufReader::new(SharedReader {
            pipe: Arc::clone(&pipes.host_to_child),
        }),
        writer: SharedWriter {
            pipe: Arc::clone(&pipes.child_to_host),
        },
    };
    // The peer owns the only writer of child_to_host and the connection owns
    // the only writer of host_to_child, so each half sees EOF when its writer
    // drops.
    let connection = RpcConnection::new(
        Box::new(SharedReader {
            pipe: Arc::clone(&pipes.child_to_host),
        }),
        Box::new(SharedWriter {
            pipe: Arc::clone(&pipes.host_to_child),
        }),
        "fixture",
        max_message_bytes,
        None,
    )
    .unwrap();
    (connection, peer)
}

#[test]
fn request_matches_numeric_and_string_ids() {
    let (connection, mut peer) = duplex(4096);
    let peer_thread = thread::spawn(move || {
        let first = peer.read_value().unwrap();
        assert_eq!(first["method"], "one");
        let first_id = first["id"].as_u64().unwrap().to_string();
        peer.send(&json!({"jsonrpc": "2.0", "id": first_id, "result": {"ok": 1}}));
        let second = peer.read_value().unwrap();
        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": second["id"],
            "result": {"ok": 2}
        }));
    });
    let (first, second) = block_on(async {
        let first = connection
            .request("one", json!({}), Duration::from_secs(2))
            .await
            .unwrap();
        let second = connection
            .request("two", json!({}), Duration::from_secs(2))
            .await
            .unwrap();
        (first, second)
    });
    assert_eq!(first, json!({"ok": 1}));
    assert_eq!(second, json!({"ok": 2}));
    peer_thread.join().unwrap();
    connection.close_input();
    connection.join_background();
}

#[test]
fn malformed_json_fails_pending_and_closes_connection() {
    let (connection, mut peer) = duplex(4096);
    let peer_thread = thread::spawn(move || {
        let _request = peer.read_value().unwrap();
        peer.send_raw("this is not json");
    });
    let error = block_on(connection.request("bad", json!({}), Duration::from_secs(2))).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Upstream);
    assert_eq!(error.phase, Some(ErrorPhase::Protocol));
    assert!(error.message.contains("invalid JSON-RPC message"));
    let second =
        block_on(connection.request("again", json!({}), Duration::from_millis(50))).unwrap_err();
    assert_eq!(second.kind, ErrorKind::Upstream);
    assert!(second.message.contains("invalid JSON-RPC message"));
    peer_thread.join().unwrap();
    connection.close_input();
    connection.join_background();
}

#[test]
fn invalid_envelope_and_wrong_id_fail_closed() {
    let (connection, mut peer) = duplex(4096);
    let peer_thread = thread::spawn(move || {
        let request = peer.read_value().unwrap();
        peer.send(&json!({"jsonrpc": "1.0", "id": request["id"], "result": {}}));
    });
    let error = block_on(connection.request("one", json!({}), Duration::from_secs(2))).unwrap_err();
    assert_eq!(error.phase, Some(ErrorPhase::Protocol));
    assert!(error.message.contains("invalid JSON-RPC envelope"));
    peer_thread.join().unwrap();
    connection.close_input();
    connection.join_background();

    let (connection, mut peer) = duplex(4096);
    let peer_thread = thread::spawn(move || {
        let _request = peer.read_value().unwrap();
        peer.send(&json!({"jsonrpc": "2.0", "id": 424242, "result": {}}));
    });
    let error = block_on(connection.request("two", json!({}), Duration::from_secs(2))).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Upstream);
    assert_eq!(error.phase, Some(ErrorPhase::Protocol));
    assert!(error.message.contains("unexpected JSON-RPC response id"));
    peer_thread.join().unwrap();
    connection.close_input();
    connection.join_background();
}

#[test]
fn oversized_incoming_line_is_rejected() {
    let (connection, mut peer) = duplex(128);
    let peer_thread = thread::spawn(move || {
        let request = peer.read_value().unwrap();
        let huge = "x".repeat(512);
        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": huge
        }));
    });
    let error = block_on(connection.request("big", json!({}), Duration::from_secs(2))).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Upstream);
    assert_eq!(error.phase, Some(ErrorPhase::Protocol));
    assert!(error.message.contains("exceeds maximum size"));
    peer_thread.join().unwrap();
    connection.close_input();
    connection.join_background();
}

#[test]
fn child_requests_echo_string_ids_and_progress_routes_to_sink() {
    let (connection, mut peer) = duplex(4096);
    let (sender, mut receiver) = futures::channel::mpsc::unbounded();
    let guard = connection.register_progress("call-1", ToolUpdateSender::new(sender));
    let peer_thread = thread::spawn(move || {
        let request = peer.read_value().unwrap();
        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": "req-7",
            "method": "unknown/method",
            "params": {}
        }));
        let response = peer.read_value().unwrap();
        assert_eq!(response["id"], json!("req-7"));
        assert_eq!(response["error"]["code"], json!(-32601));
        peer.send(&json!({
            "jsonrpc": "2.0",
            "method": "progress",
            "params": {"call_id": "call-1", "update": {"n": 1}}
        }));
        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": 77,
            "method": "progress",
            "params": {"call_id": "call-1", "update": {"n": 2}}
        }));
        let progress_response = peer.read_value().unwrap();
        assert_eq!(progress_response["id"], json!(77));
        assert_eq!(progress_response["result"], Value::Null);
        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": "done"
        }));
    });
    let result = block_on(connection.request("work", json!({}), Duration::from_secs(2))).unwrap();
    assert_eq!(result, json!("done"));
    peer_thread.join().unwrap();
    drop(guard);
    let mut updates = Vec::new();
    while let Ok(update) = receiver.try_recv() {
        updates.push(update);
    }
    assert_eq!(updates, vec![json!({"n": 1}), json!({"n": 2})]);
    connection.close_input();
    connection.join_background();
}

#[test]
fn cancellation_sends_cancel_notification_and_ignores_late_response() {
    let (connection, mut peer) = duplex(4096);
    let token = CancellationToken::new();
    let canceller_token = token.clone();
    let peer_thread = thread::spawn(move || {
        let request = peer.read_value().unwrap();
        let cancelled = peer.read_value().unwrap();
        assert_eq!(cancelled["method"], "$/cancel");
        assert_eq!(cancelled["params"]["call_id"], "call-1");
        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": {"late": true}
        }));
        let next = peer.read_value().unwrap();
        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": next["id"],
            "result": "second"
        }));
    });
    let canceller = thread::spawn(move || {
        thread::sleep(Duration::from_millis(30));
        canceller_token.cancel();
    });
    let started = Instant::now();
    let cancel_params = json!({"call_id": "call-1"});
    let error = block_on(connection.request_cancellable(
        "slow",
        json!({}),
        Duration::from_secs(5),
        Some(&token),
        Some(("$/cancel", cancel_params)),
    ))
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(1));
    let second = block_on(connection.request("next", json!({}), Duration::from_secs(2))).unwrap();
    assert_eq!(second, json!("second"));
    canceller.join().unwrap();
    peer_thread.join().unwrap();
    connection.close_input();
    connection.join_background();
}

#[test]
fn timeout_returns_timeout_and_ignores_late_response() {
    let (connection, mut peer) = duplex(4096);
    let peer_thread = thread::spawn(move || {
        let request = peer.read_value().unwrap();
        let cancelled = peer.read_value().unwrap();
        assert_eq!(cancelled["method"], "$/cancel");
        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": {"late": true}
        }));
        let next = peer.read_value().unwrap();
        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": next["id"],
            "result": {"ok": true}
        }));
    });
    let started = Instant::now();
    let error = block_on(connection.request_cancellable(
        "slow",
        json!({}),
        Duration::from_millis(40),
        None,
        Some(("$/cancel", json!({"call_id": "t1"}))),
    ))
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Timeout);
    assert!(started.elapsed() < Duration::from_secs(1));
    let next = block_on(connection.request("next", json!({}), Duration::from_secs(2))).unwrap();
    assert_eq!(next, json!({"ok": true}));
    peer_thread.join().unwrap();
    connection.close_input();
    connection.join_background();
}

#[test]
fn dropping_request_future_removes_pending_and_ignores_late_response() {
    let (connection, mut peer) = duplex(4096);
    let future = connection.request("one", json!({}), Duration::from_secs(5));
    assert!(future.now_or_never().is_none());
    {
        let state = connection.inner.lock_state();
        assert!(state.pending.is_empty());
        assert!(state.abandoned.contains(&RpcId::Number(1)));
    }
    let peer_thread = thread::spawn(move || {
        let first = peer.read_value().unwrap();
        assert_eq!(first["method"], "one");
        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": first["id"],
            "result": {"late": true}
        }));
        let second = peer.read_value().unwrap();
        assert_eq!(second["method"], "two");
        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": second["id"],
            "result": "second"
        }));
    });
    let second = block_on(connection.request("two", json!({}), Duration::from_secs(2))).unwrap();
    assert_eq!(second, json!("second"));
    peer_thread.join().unwrap();
    assert_eq!(connection.inner.lock_state().abandoned.len(), 0);
    connection.close_input();
    connection.join_background();
}

#[test]
fn dropping_cancellable_request_future_sends_cancel_and_cleans_up() {
    let (connection, mut peer) = duplex(4096);
    let token = CancellationToken::new();
    let future = connection.request_cancellable(
        "slow",
        json!({}),
        Duration::from_secs(5),
        Some(&token),
        Some(("$/cancel", json!({"call_id": "drop-1"}))),
    );
    assert!(future.now_or_never().is_none());
    {
        let state = connection.inner.lock_state();
        assert!(state.pending.is_empty());
        assert!(state.abandoned.contains(&RpcId::Number(1)));
    }
    let peer_thread = thread::spawn(move || {
        let request = peer.read_value().unwrap();
        assert_eq!(request["method"], "slow");
        let cancel = peer.read_value().unwrap();
        assert_eq!(cancel["method"], "$/cancel");
        assert_eq!(cancel["params"]["call_id"], "drop-1");
        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": {"late": true}
        }));
        let next = peer.read_value().unwrap();
        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": next["id"],
            "result": "ok"
        }));
    });
    let next = block_on(connection.request("next", json!({}), Duration::from_secs(2))).unwrap();
    assert_eq!(next, json!("ok"));
    peer_thread.join().unwrap();
    connection.close_input();
    connection.join_background();
}

#[test]
fn abandoned_ids_are_bounded_and_evict_oldest() {
    let (connection, peer) = duplex(4096);
    for id in 0..(MAX_ABANDONED_IDS as u64 + 5) {
        let (sender, _receiver) = futures::channel::oneshot::channel();
        connection.inner.lock_state().pending.insert(
            id,
            PendingRequest {
                method: "abandoned".to_string(),
                sender,
            },
        );
        assert!(connection.inner.abandon_pending(id));
    }
    let state = connection.inner.lock_state();
    assert_eq!(state.abandoned.len(), MAX_ABANDONED_IDS);
    assert!(!state.abandoned.contains(&RpcId::Number(0)));
    assert!(!state.abandoned.contains(&RpcId::Number(4)));
    assert!(state.abandoned.contains(&RpcId::Number(5)));
    assert!(
        state
            .abandoned
            .contains(&RpcId::Number(MAX_ABANDONED_IDS as u64 + 4))
    );
    drop(state);
    drop(peer);
    connection.close_input();
    connection.join_background();
}

#[test]
fn log_and_notify_child_messages_are_accepted_without_failing_connection() {
    let (connection, mut peer) = duplex(4096);
    let peer_thread = thread::spawn(move || {
        let request = peer.read_value().unwrap();
        peer.send(&json!({
            "jsonrpc": "2.0",
            "method": "log",
            "params": {"level": "info", "message": "hello"}
        }));
        peer.send(&json!({
            "jsonrpc": "2.0",
            "method": "notify",
            "params": {"topic": "x"}
        }));
        peer.send(&json!({
            "jsonrpc": "2.0",
            "method": "unknown/notification",
            "params": {}
        }));
        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": "log-1",
            "method": "log",
            "params": {"message": "request-form"}
        }));
        let response = peer.read_value().unwrap();
        assert_eq!(response["id"], json!("log-1"));
        assert_eq!(response["result"], Value::Null);
        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": {"ok": true}
        }));
    });
    let result = block_on(connection.request("work", json!({}), Duration::from_secs(2))).unwrap();
    assert_eq!(result, json!({"ok": true}));
    peer_thread.join().unwrap();
    connection.close_input();
    connection.join_background();
}

#[test]
fn late_response_after_eviction_warns_and_keeps_connection_healthy() {
    let (connection, mut peer) = duplex(4096);
    for id in 0..(MAX_ABANDONED_IDS as u64 + 2) {
        let (sender, _receiver) = futures::channel::oneshot::channel();
        connection.inner.lock_state().pending.insert(
            id,
            PendingRequest {
                method: "abandoned".to_string(),
                sender,
            },
        );
        assert!(connection.inner.abandon_pending(id));
    }
    assert!(connection.inner.lock_state().abandoned.has_evicted());

    let peer_thread = thread::spawn(move || {
        // Send response for an evicted id before answering the live request.
        peer.send(&json!({"jsonrpc": "2.0", "id": 0, "result": {"late": true}}));
        let req = peer.read_value().unwrap();
        peer.send(&json!({"jsonrpc": "2.0", "id": req["id"], "result": "still-alive"}));
    });
    let res = block_on(connection.request("ping", json!({}), Duration::from_secs(2))).unwrap();
    assert_eq!(res, json!("still-alive"));
    peer_thread.join().unwrap();
    connection.close_input();
    connection.join_background();
}
