use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use crate::common::{RunBehavior, TestEnv, prompt_params};
use loom_app_server::serve;
use loom_protocol::SessionEvent;
use serde_json::{Value, json};
use tokio::io::{AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::sync::Notify;

#[derive(Default)]
struct GatedWriterState {
    bytes: Vec<u8>,
    blocked: bool,
    waker: Option<Waker>,
}

struct GatedWriter {
    state: Arc<Mutex<GatedWriterState>>,
    dropped: Arc<AtomicBool>,
    blocked: Arc<Notify>,
}

impl Drop for GatedWriter {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

impl AsyncWrite for GatedWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let mut state = self.state.lock().expect("writer state lock");
        if state.blocked {
            state.waker = Some(cx.waker().clone());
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

fn block_writer(state: &Arc<Mutex<GatedWriterState>>) {
    state.lock().expect("writer state lock").blocked = true;
}

fn unblock_writer(state: &Arc<Mutex<GatedWriterState>>) {
    let waker = {
        let mut state = state.lock().expect("writer state lock");
        state.blocked = false;
        state.waker.take()
    };
    if let Some(waker) = waker {
        waker.wake();
    }
}

fn written_messages(state: &Arc<Mutex<GatedWriterState>>) -> Vec<Value> {
    let state = state.lock().expect("writer state lock");
    String::from_utf8_lossy(&state.bytes)
        .split('\n')
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

async fn wait_for_response(state: &Arc<Mutex<GatedWriterState>>, id: i64) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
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
async fn acknowledged_prompt_starts_turn_when_delete_races_behind_backpressure() {
    let env = TestEnv::new(vec![RunBehavior::WaitCancel]);
    let mut config = env.server_config();
    config.outbound_capacity = 1;
    let factory = env.factory.clone();
    let shared = Arc::new(Mutex::new(GatedWriterState::default()));
    let dropped = Arc::new(AtomicBool::new(false));
    let blocked = Arc::new(Notify::new());
    let writer = GatedWriter {
        state: shared.clone(),
        dropped: dropped.clone(),
        blocked: blocked.clone(),
    };
    let (mut client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (server_read, _server_write) = tokio::io::split(server_io);
    let handle = tokio::spawn(async move { serve(server_read, writer, config, factory).await });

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

    // Backpressure holds the prompt response in the writer while the prompt
    // handler keeps the runtime state lock across the queued user events.
    block_writer(&shared);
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
    tokio::time::sleep(Duration::from_millis(100)).await;

    // The prompt handler is now waiting on the full outbound queue while
    // holding the state lock; delete must not flip the deleting flag and drop
    // the already acknowledged turn.
    send_request(
        &mut client_io,
        4,
        "session/delete",
        json!({"session_id": session_id}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    unblock_writer(&shared);

    let delete_response = wait_for_response(&shared, 4).await;
    assert!(
        delete_response.get("error").is_none(),
        "delete failed: {delete_response}"
    );
    let prompt_response = wait_for_response(&shared, 3).await;
    let messages = written_messages(&shared);
    let events: Vec<SessionEvent> = messages
        .iter()
        .filter(|message| message.get("method").and_then(Value::as_str) == Some("session/event"))
        .filter_map(|message| message.get("params").cloned())
        .filter_map(|params| {
            serde_json::from_value::<loom_protocol::SessionEventParams>(params).ok()
        })
        .filter(|params| params.session_id == session_id)
        .map(|params| params.event)
        .collect();
    if prompt_response.get("error").is_none() {
        assert!(
            events.iter().any(|event| matches!(
                event,
                SessionEvent::MessageEnd { message, .. }
                    if message.role == loom_core::Role::User
            )),
            "acknowledged prompt must emit its user message: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, SessionEvent::TurnStart { .. })),
            "acknowledged prompt must start its turn: {events:?}"
        );
    } else {
        assert_eq!(
            prompt_response["error"]["code"], -32002,
            "rejected prompt must report session_not_found: {prompt_response}"
        );
    }

    drop(client_io);
    let outcome = tokio::time::timeout(Duration::from_secs(3), handle)
        .await
        .expect("serve must shut down")
        .expect("serve task join");
    assert!(outcome.is_ok(), "serve failed: {outcome:?}");
    assert!(dropped.load(Ordering::SeqCst), "writer must be dropped");
}
