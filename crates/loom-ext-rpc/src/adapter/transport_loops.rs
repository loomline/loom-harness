//! Async writer, stdout reader, exit supervisor loops, and inbound RPC
//! dispatch for [`RpcAsyncTransport`](super::transport::RpcAsyncTransport).

use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::Ordering;

use loom_core::{ErrorKind, ErrorPhase, LoomError, ModelEvent};
use loom_ext::abi::{ServiceCall, ServiceError};
use serde_json::Value;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{Notify, mpsc};

use crate::adapter::protocol::{ServiceInvokeParams, service_error_to_rpc};
use crate::adapter::transport::{PendingRequest, TASK_JOIN_TIMEOUT, TransportInner, WriterCmd};
use crate::adapter::transport_io::{read_bounded_json_line, sanitize_nested_tool_params};
use crate::protocol::{
    IncomingMessage, ProgressParams, RpcErrorObject, RpcId, error_response_envelope,
    parse_incoming, response_envelope,
};

impl TransportInner {
    fn handle_response(&self, id: RpcId, outcome: Result<Value, RpcErrorObject>) {
        enum Lookup {
            Found(PendingRequest),
            Abandoned,
            Closed,
            Unknown,
        }
        let lookup = {
            let mut state = self.lock_state();
            let pending = match &id {
                RpcId::Number(number) => state.pending.remove(number),
                RpcId::String(_) => None,
            };
            if let Some(pending) = pending {
                Lookup::Found(pending)
            } else if state.abandoned.remove(&id) {
                Lookup::Abandoned
            } else if state.closed.is_some() {
                Lookup::Closed
            } else {
                Lookup::Unknown
            }
        };
        match lookup {
            Lookup::Found(pending) => {
                let result = match outcome {
                    Ok(value) => Ok(value),
                    Err(error) => Err(error.to_loom_error(&pending.method)),
                };
                let _ = pending.sender.send(result);
            }
            Lookup::Abandoned | Lookup::Closed => {}
            Lookup::Unknown => {
                // Unknown or evicted abandoned ids must not tear down a healthy
                // bidirectional connection.
                tracing::warn!(
                    target: "loom_ext_rpc",
                    extension = %self.extension_id,
                    response_id = %id,
                    "ignoring unknown or evicted JSON-RPC response id"
                );
            }
        }
    }

    fn handle_progress(&self, params: Value) -> Result<(), RpcErrorObject> {
        let params: ProgressParams = serde_json::from_value(params).map_err(|error| {
            RpcErrorObject::invalid_params(format!("invalid progress params: {error}"))
        })?;
        let sender = self
            .lock_state()
            .progress
            .get(&params.call_id)
            .map(|(_, sender)| sender.clone());
        if let Some(sender) = sender {
            let _ = sender.send(params.update);
        }
        Ok(())
    }

    fn handle_provider_stream_event(&self, params: Value) -> Result<(), RpcErrorObject> {
        let call_id = params
            .get("call_id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| {
                RpcErrorObject::invalid_params(
                    "provider/stream_event requires non-empty string `call_id`",
                )
            })?;
        let raw_event = params.get("event").ok_or_else(|| {
            RpcErrorObject::invalid_params("provider/stream_event requires `event`")
        })?;
        let entry = self
            .lock_state()
            .provider_streams
            .get(call_id)
            .map(|(_, sender, emitted)| (sender.clone(), Arc::clone(emitted)));
        let Some((sender, emitted)) = entry else {
            return Ok(());
        };
        match serde_json::from_value::<ModelEvent>(raw_event.clone()) {
            Ok(event) => {
                emitted.fetch_add(1, Ordering::AcqRel);
                let _ = sender.unbounded_send(event);
                Ok(())
            }
            Err(error) => {
                let message = format!("invalid provider/stream_event payload: {error}");
                emitted.fetch_add(1, Ordering::AcqRel);
                let _ =
                    sender.unbounded_send(ModelEvent::Error(LoomError::provider(message.clone())));
                Err(RpcErrorObject::invalid_params(message))
            }
        }
    }

    async fn dispatch_incoming_request(self: Arc<Self>, id: Value, method: String, params: Value) {
        let outcome = match method.as_str() {
            "service/invoke" => self.handle_service_invoke(params).await,
            "tool/progress" | "progress" => self.handle_progress(params).map(|()| Value::Null),
            "provider/stream_event" => self
                .handle_provider_stream_event(params)
                .map(|()| Value::Null),
            "log" | "notify" => {
                tracing::debug!(
                    target: "loom_ext_rpc",
                    extension = %self.extension_id,
                    method = %method,
                    "extension notification request"
                );
                Ok(Value::Null)
            }
            _ => Err(RpcErrorObject::method_not_found(&method)),
        };
        let envelope = match outcome {
            Ok(result) => response_envelope(&id, result),
            Err(error) => error_response_envelope(&id, &error),
        };
        if let Err(error) = self.send_value(&envelope).await {
            tracing::debug!(
                target: "loom_ext_rpc",
                extension = %self.extension_id,
                method = %method,
                error = %error.message,
                "failed to send response to plugin request"
            );
        }
    }

    async fn handle_service_invoke(&self, params: Value) -> Result<Value, RpcErrorObject> {
        let parsed: ServiceInvokeParams = serde_json::from_value(params).map_err(|error| {
            RpcErrorObject::invalid_params(format!("invalid service/invoke params: {error}"))
        })?;
        if parsed.service.trim().is_empty() || parsed.method.trim().is_empty() {
            return Err(RpcErrorObject::invalid_params(
                "service/invoke requires non-empty `service` and `method`",
            ));
        }
        if parsed.scope.is_some() {
            tracing::debug!(
                target: "loom_ext_rpc",
                extension = %self.extension_id,
                service = %parsed.service,
                method = %parsed.method,
                "ignoring plugin-supplied scope in service/invoke; using authoritative host scope"
            );
        }
        let caller = self
            .resolve_service_caller(parsed.call_id.as_deref(), parsed.call_lease.as_ref())
            .map_err(|error| service_error_to_rpc(&error))?;
        let mut service_params = parsed.params;
        if parsed.service == loom_ext::abi::SERVICE_NESTED_TOOL
            && matches!(parsed.method.as_str(), "execute" | "execute_tool")
        {
            sanitize_nested_tool_params(&mut service_params, caller.host_call_id.as_deref());
        }
        let call = ServiceCall {
            extension_id: self.extension_id.clone(),
            generation: self.generation,
            scope: caller.scope,
            cancel: caller.cancel,
            service: parsed.service,
            method: parsed.method,
            params: service_params,
            lease: caller.lease,
        };
        self.router
            .invoke(call)
            .await
            .map_err(|error: ServiceError| service_error_to_rpc(&error))
    }
}

pub(super) async fn writer_loop(
    inner: Weak<TransportInner>,
    extension_id: String,
    mut stdin: ChildStdin,
    mut frame_rx: mpsc::Receiver<WriterCmd>,
    mut cancel_rx: mpsc::Receiver<Vec<u8>>,
) {
    let mut cancel_open = true;
    loop {
        tokio::select! {
            biased;
            maybe_cancel = cancel_rx.recv(), if cancel_open => {
                match maybe_cancel {
                    Some(bytes) => {
                        if let Err(error) = write_and_flush(&mut stdin, &bytes).await {
                            if let Some(inner) = inner.upgrade() {
                                inner.fail_closed(write_error(&extension_id, error));
                            }
                            break;
                        }
                    }
                    // Disable only the cancel lane so queued frames (including
                    // `shutdown` notifications) finish draining before stdin EOF.
                    None => cancel_open = false,
                }
            }
            maybe_cmd = frame_rx.recv() => {
                match maybe_cmd {
                    Some(WriterCmd::Frame(bytes)) => {
                        if let Err(error) = write_and_flush(&mut stdin, &bytes).await {
                            if let Some(inner) = inner.upgrade() {
                                inner.fail_closed(write_error(&extension_id, error));
                            }
                            break;
                        }
                    }
                    Some(WriterCmd::Close) | None => break,
                }
            }
        }
    }
    let _ = stdin.shutdown().await;
    drop(stdin);
}

async fn write_and_flush(stdin: &mut ChildStdin, bytes: &[u8]) -> std::io::Result<()> {
    stdin.write_all(bytes).await?;
    stdin.flush().await
}

fn write_error(extension_id: &str, error: std::io::Error) -> LoomError {
    LoomError::new(
        ErrorKind::Upstream,
        format!("extension process exited: failed to write to `{extension_id}`: {error}"),
    )
    .with_phase(ErrorPhase::Transport)
}

pub(super) async fn reader_loop(
    inner: Weak<TransportInner>,
    max_bytes: usize,
    stdout: ChildStdout,
) {
    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    loop {
        match read_bounded_json_line(&mut reader, &mut line, max_bytes).await {
            Ok(Some(raw)) => {
                if raw.iter().all(|b| b.is_ascii_whitespace()) {
                    continue;
                }
                let Some(inner) = inner.upgrade() else {
                    break;
                };
                let value: Value = match serde_json::from_slice(raw) {
                    Ok(value) => value,
                    Err(error) => {
                        inner.fail_closed(
                            LoomError::new(
                                ErrorKind::Upstream,
                                format!("invalid JSON-RPC message: {error}"),
                            )
                            .with_phase(ErrorPhase::Protocol),
                        );
                        break;
                    }
                };
                match parse_incoming(value) {
                    Ok(IncomingMessage::Response { id, outcome }) => {
                        inner.handle_response(id, outcome);
                    }
                    Ok(IncomingMessage::Request { id, method, params }) => {
                        let permit = match Arc::clone(&inner.incoming_permits).try_acquire_owned() {
                            Ok(permit) => permit,
                            Err(_) => {
                                let error = RpcErrorObject::new(
                                    -32002,
                                    "too many concurrent incoming plugin requests",
                                );
                                let _ = inner
                                    .send_value(&error_response_envelope(&id, &error))
                                    .await;
                                continue;
                            }
                        };
                        let task_inner = Arc::clone(&inner);
                        tokio::spawn(async move {
                            let _permit = permit;
                            task_inner
                                .dispatch_incoming_request(id, method, params)
                                .await;
                        });
                    }
                    Ok(IncomingMessage::Notification { method, params }) => match method.as_str() {
                        "tool/progress" | "progress" => {
                            if let Err(error) = inner.handle_progress(params) {
                                tracing::debug!(
                                    target: "loom_ext_rpc",
                                    extension = %inner.extension_id,
                                    error = %error.message,
                                    "ignoring malformed progress notification"
                                );
                            }
                        }
                        "provider/stream_event" => {
                            if let Err(error) = inner.handle_provider_stream_event(params) {
                                tracing::debug!(
                                    target: "loom_ext_rpc",
                                    extension = %inner.extension_id,
                                    error = %error.message,
                                    "ignoring malformed provider/stream_event notification"
                                );
                            }
                        }
                        "log" | "notify" => {
                            tracing::debug!(
                                target: "loom_ext_rpc",
                                extension = %inner.extension_id,
                                method = %method,
                                "extension log notification"
                            );
                        }
                        other => {
                            tracing::debug!(
                                target: "loom_ext_rpc",
                                extension = %inner.extension_id,
                                method = %other,
                                "ignoring unknown extension notification"
                            );
                        }
                    },
                    Err(error) => {
                        inner.fail_closed(error);
                        break;
                    }
                }
            }
            Ok(None) => {
                if let Some(inner) = inner.upgrade() {
                    inner.fail_closed(
                        LoomError::new(
                            ErrorKind::Upstream,
                            format!(
                                "extension process exited: stdout closed for `{}`",
                                inner.extension_id
                            ),
                        )
                        .with_phase(ErrorPhase::Transport),
                    );
                }
                break;
            }
            Err(error) => {
                if let Some(inner) = inner.upgrade() {
                    inner.fail_closed(error);
                }
                break;
            }
        }
    }
}

pub(super) async fn supervisor_loop(
    inner: Weak<TransportInner>,
    kill_notify: Arc<Notify>,
    mut child: Child,
) {
    let status = tokio::select! {
        status = child.wait() => status,
        _ = kill_notify.notified() => {
            let _ = child.start_kill();
            match tokio::time::timeout(TASK_JOIN_TIMEOUT, child.wait()).await {
                Ok(status) => status,
                Err(_) => {
                    if let Some(inner) = inner.upgrade() {
                        inner.exited.store(true, Ordering::SeqCst);
                        inner.exit_notify.notify_waiters();
                        inner.fail_closed(
                            LoomError::new(
                                ErrorKind::Upstream,
                                format!(
                                    "extension process exited: timed out reaping `{}`",
                                    inner.extension_id
                                ),
                            )
                            .with_phase(ErrorPhase::Transport),
                        );
                    }
                    return;
                }
            }
        }
    };
    let Some(inner) = inner.upgrade() else {
        return;
    };
    match status {
        Ok(status) => {
            inner.record_exit(status);
            let shutting_down = inner.shutdown_started.load(Ordering::SeqCst);
            let message = if shutting_down {
                format!("extension process exited: {status}")
            } else {
                format!("extension process exited unexpectedly: {status}")
            };
            inner.fail_closed(
                LoomError::new(ErrorKind::Upstream, message).with_phase(ErrorPhase::Transport),
            );
        }
        Err(error) => {
            inner.exited.store(true, Ordering::SeqCst);
            inner.exit_notify.notify_waiters();
            inner.fail_closed(
                LoomError::new(
                    ErrorKind::Upstream,
                    format!(
                        "extension process exited: wait failed for `{}`: {error}",
                        inner.extension_id
                    ),
                )
                .with_phase(ErrorPhase::Transport),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;
    use tokio::process::Command;

    #[tokio::test]
    async fn writer_loop_drains_queued_shutdown_frame_after_cancel_channel_closes() {
        let mut child = Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn cat");
        let stdin = child.stdin.take().expect("piped stdin");
        let mut stdout = child.stdout.take().expect("piped stdout");

        let (frame_tx, frame_rx) = mpsc::channel(4);
        let (cancel_tx, cancel_rx) = mpsc::channel(4);
        let shutdown_frame = br#"{"jsonrpc":"2.0","method":"shutdown","params":{}}"#.to_vec();
        frame_tx
            .send(WriterCmd::Frame(shutdown_frame.clone()))
            .await
            .unwrap();
        frame_tx.send(WriterCmd::Close).await.unwrap();
        // Close cancel lane BEFORE writer_loop starts polling so the biased
        // select arm observes None immediately.
        drop(cancel_tx);
        drop(frame_tx);

        writer_loop(
            Weak::new(),
            "ext-test".to_string(),
            stdin,
            frame_rx,
            cancel_rx,
        )
        .await;

        let mut received = Vec::new();
        stdout.read_to_end(&mut received).await.unwrap();
        let status = child.wait().await.unwrap();
        assert!(status.success(), "cat exited with {status}");
        assert_eq!(
            received, shutdown_frame,
            "writer_loop must flush queued shutdown frame before closing stdin"
        );
    }
}
