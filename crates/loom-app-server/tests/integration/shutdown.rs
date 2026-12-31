use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use crate::common::{RunBehavior, TestEnv, prompt_params};
use loom_app_server::serve;
use serde_json::{Value, json};
use tokio::io::{AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::sync::Notify;

struct BlockingWriter {
    dropped: Arc<AtomicBool>,
    blocked: Arc<Notify>,
}

impl Drop for BlockingWriter {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

impl AsyncWrite for BlockingWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.blocked.notify_one();
        Poll::Pending
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn serve_aborts_blocked_writer_before_returning() {
    let env = TestEnv::new(vec![]);
    let config = env.server_config();
    let factory = env.factory.clone();
    let dropped = Arc::new(AtomicBool::new(false));
    let blocked = Arc::new(Notify::new());
    let writer = BlockingWriter {
        dropped: dropped.clone(),
        blocked: blocked.clone(),
    };
    let (mut client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (server_read, _server_write) = tokio::io::split(server_io);
    let handle = tokio::spawn(async move { serve(server_read, writer, config, factory).await });

    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "client_info": {"name": "test-client", "version": "0.1.0"},
            "protocol_version": 1
        }
    });
    let line = serde_json::to_string(&request).expect("serialize initialize");
    loom_protocol::write_frame(&mut client_io, &line)
        .await
        .expect("write initialize");
    client_io.flush().await.expect("flush initialize");
    tokio::time::timeout(Duration::from_secs(2), blocked.notified())
        .await
        .expect("writer task must block writing the initialize response");

    drop(client_io);
    let outcome = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("serve must finish after bounded writer shutdown")
        .expect("serve task join");
    assert!(outcome.is_ok(), "serve failed: {outcome:?}");
    assert!(
        dropped.load(Ordering::SeqCst),
        "blocked writer task must be aborted before serve returns"
    );
}

#[derive(Default)]
struct SharedWriterState {
    bytes: Vec<u8>,
    blocked: bool,
}

struct SharedWriter {
    state: Arc<Mutex<SharedWriterState>>,
    dropped: Arc<AtomicBool>,
    blocked: Arc<Notify>,
}

impl Drop for SharedWriter {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

impl AsyncWrite for SharedWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let mut state = self.state.lock().expect("writer state lock");
        if state.blocked {
            drop(state);
            self.blocked.notify_one();
            return Poll::Pending;
        }
        state.bytes.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

fn written_messages(state: &Arc<Mutex<SharedWriterState>>) -> Vec<Value> {
    let state = state.lock().expect("writer state lock");
    String::from_utf8_lossy(&state.bytes)
        .split('\n')
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

async fn wait_for_response(state: &Arc<Mutex<SharedWriterState>>, id: i64) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(message) = written_messages(state)
            .into_iter()
            .find(|message| message.get("id").and_then(Value::as_i64) == Some(id))
        {
            return message;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for response {id}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn send_request(client: &mut DuplexStream, id: i64, method: &str, params: Value) {
    let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    let line = serde_json::to_string(&request).expect("serialize request");
    loom_protocol::write_frame(client, &line)
        .await
        .expect("write frame");
    client.flush().await.expect("flush frame");
}

#[tokio::test]
async fn serve_shuts_down_with_active_turn_under_outbound_backpressure() {
    let env = TestEnv::new(vec![RunBehavior::WaitCancel]);
    let mut config = env.server_config();
    config.outbound_capacity = 4;
    let factory = env.factory.clone();
    let shared = Arc::new(Mutex::new(SharedWriterState::default()));
    let dropped = Arc::new(AtomicBool::new(false));
    let blocked = Arc::new(Notify::new());
    let writer = SharedWriter {
        state: shared.clone(),
        dropped: dropped.clone(),
        blocked: blocked.clone(),
    };
    let (mut client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (server_read, _server_write) = tokio::io::split(server_io);
    let mut handle = tokio::spawn(async move { serve(server_read, writer, config, factory).await });

    send_request(
        &mut client_io,
        1,
        "initialize",
        json!({
            "client_info": {"name": "test-client", "version": "0.1.0"},
            "protocol_version": 1
        }),
    )
    .await;
    wait_for_response(&shared, 1).await;

    send_request(&mut client_io, 2, "session/create", json!({})).await;
    let created = wait_for_response(&shared, 2).await;
    let session_id = created["result"]["session_id"]
        .as_str()
        .expect("session id")
        .to_string();

    // From here the writer blocks forever while the bounded outbound queue is
    // drained by a running turn that emits more events than its capacity.
    shared.lock().expect("writer state lock").blocked = true;
    send_request(
        &mut client_io,
        3,
        "session/prompt",
        prompt_params(&session_id, "hello", "follow_up"),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(2), blocked.notified())
        .await
        .expect("writer must block on the prompt response");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while env.inputs().is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "turn did not start");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Give the turn task time to fill the queue and wait on the outbound send
    // while holding the runtime state lock.
    tokio::time::sleep(Duration::from_millis(100)).await;

    drop(client_io);
    let outcome = match tokio::time::timeout(Duration::from_secs(4), &mut handle).await {
        Ok(joined) => joined.expect("serve task join"),
        Err(_) => {
            handle.abort();
            panic!("serve must finish despite outbound backpressure");
        }
    };
    outcome.expect("serve failed");
    assert!(
        dropped.load(Ordering::SeqCst),
        "blocked writer task must be dropped before serve returns"
    );
}
